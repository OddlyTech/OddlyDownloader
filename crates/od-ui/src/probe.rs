//! P0 desktop probe: ten thousand virtual rows, live updates and an IME field.

use std::rc::Rc;
use std::time::Duration;

use fluent_bundle::FluentArgs;
use gpui_kit::component::{
    ActiveTheme as _,
    button::Button,
    input::{Input, InputState},
    progress::Progress,
    scroll::Scrollbar,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, FocusHandle, IntoElement,
    ParentElement as _, Render, Role, ScrollStrategy, Styled as _, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, div, prelude::*, px, size,
    uniform_list,
};

use crate::localization::{Language, Localizer};
use crate::tasks::SyntheticTasks;
use crate::tray;

const SPIKE_ROWS: usize = 10_000;

pub fn run_probe(locale: Option<&str>, tray_enabled: bool) {
    let system = sys_locale::get_locale();
    let language = Language::from_tag(locale.or(system.as_deref()).unwrap_or("zh-CN"));
    let strings = Rc::new(Localizer::new(language));
    gpui_kit::application()
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() && !cx.has_global::<tray::TrayProbe>() {
                    cx.quit();
                }
            })
            .detach();
            show_probe_window(strings.clone(), tray_enabled, cx);
            if tray_enabled {
                cx.defer(move |cx| {
                    tray::init(strings, cx).expect("failed to create the tray validation icon");
                });
            }
        });
}

pub(crate) fn show_probe_window(strings: Rc<Localizer>, tray_enabled: bool, cx: &mut App) {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1120.), px(760.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(strings.text("app-title").into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| MainView::new(strings, tray_enabled, window, cx))
    })
    .expect("failed to open the validation window");
    cx.activate(true);
}

struct MainView {
    strings: Rc<Localizer>,
    tasks: SyntheticTasks,
    input: Entity<InputState>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    selected: usize,
    updating: bool,
    tray_enabled: bool,
}

impl MainView {
    fn new(
        strings: Rc<Localizer>,
        tray_enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(strings.text("ime-placeholder")));
        cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                // Entity mutation happens through the GPUI context, never on
                // a background executor or a download runtime thread.
                if view
                    .update(cx, |view, cx| {
                        if view.updating {
                            view.tasks.tick();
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
            strings,
            tasks: SyntheticTasks::new(SPIKE_ROWS),
            input,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            selected: 0,
            updating: true,
            tray_enabled,
        }
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = index.min(self.tasks.rows.len().saturating_sub(1));
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = &self.tasks.rows[index];
        let state = self.strings.text(row.state.label_key());
        let mut args = FluentArgs::new();
        args.set("done", self.strings.bytes(row.done));
        args.set("size", self.strings.bytes(row.size));
        args.set("state", state);
        args.set("name", row.name.clone());
        args.set("percent", format!("{:.0}", row.percent()));
        args.set("speed", self.strings.bytes(row.speed));
        let background = if self.selected == index {
            cx.theme().accent
        } else {
            cx.theme().background
        };
        div()
            .id(("task", row.id))
            .role(Role::ListItem)
            .aria_label(self.strings.format("task-accessible", Some(&args)))
            .h(px(56.))
            .w_full()
            .flex()
            .items_center()
            .gap_4()
            .px_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(background)
            .cursor_pointer()
            .on_click(cx.listener(move |view, _, window, cx| {
                view.selected = index;
                window.focus(&view.focus, cx);
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(row.name.clone()))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.strings.format("row-details", Some(&args))),
                    ),
            )
            .child(
                Progress::new(("progress", row.id))
                    .value(row.percent())
                    .w(px(180.)),
            )
            .child(
                div()
                    .w(px(120.))
                    .text_right()
                    .text_sm()
                    .child(if row.speed > 0 {
                        self.strings.format("transfer-speed", Some(&args))
                    } else {
                        self.strings.text(row.state.label_key())
                    }),
            )
            .into_any_element()
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut args = FluentArgs::new();
        args.set("count", SPIKE_ROWS.to_string());
        args.set("name", self.tasks.rows[self.selected].name.clone());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_xl().child(self.strings.text("spike-title")))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.strings.text("spike-note")),
                    )
                    .when(self.tray_enabled, |view| {
                        view.child(div().text_sm().child(self.strings.text("tray-note")))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .child(self.strings.format("task-count", Some(&args))),
                            )
                            .child(
                                Button::new("toggle-updates")
                                    .label(self.strings.text(if self.updating {
                                        "pause-simulation"
                                    } else {
                                        "resume-simulation"
                                    }))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.updating = !view.updating;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("first-task")
                                    .label(self.strings.text("jump-first"))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.select(0, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("last-task")
                                    .label(self.strings.text("jump-last"))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.select(SPIKE_ROWS - 1, window, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(self.strings.text("ime-label"))
                            .child(
                                Input::new(&self.input)
                                    .id("ime-check")
                                    .aria_label(self.strings.text("ime-label"))
                                    .w(px(480.)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("task-list")
                    .relative()
                    .role(Role::List)
                    .aria_label(self.strings.text("task-list"))
                    .track_focus(&self.focus)
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .on_key_down(
                        cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                            let index = match event.keystroke.key.as_str() {
                                "up" => view.selected.saturating_sub(1),
                                "down" => (view.selected + 1).min(SPIKE_ROWS - 1),
                                "home" => 0,
                                "end" => SPIKE_ROWS - 1,
                                _ => return,
                            };
                            view.select(index, window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        uniform_list(
                            "synthetic-tasks",
                            SPIKE_ROWS,
                            cx.processor(|view, range: std::ops::Range<usize>, _, cx| {
                                range.map(|index| view.row(index, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    )
                    .child(
                        Scrollbar::vertical(&self.scroll)
                            .viewport_from_layout()
                            .max_fps(60),
                    ),
            )
            .child(
                div()
                    .px_4()
                    .py_2()
                    .flex()
                    .justify_between()
                    .text_sm()
                    .child(self.strings.format("selected-task", Some(&args)))
                    .child(self.strings.text("keyboard-hint")),
            )
    }
}
