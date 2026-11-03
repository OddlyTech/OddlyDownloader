//! Native callbacks enqueue actions; icon and windows remain on the GUI thread.

use gpui_kit::{App, Global, Task};
use tray_icon::{
    MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};

use crate::desktop::{Controller, DesktopState, TaskAction, show_window};

#[derive(Clone, Copy)]
enum Action {
    Show,
    Start,
    Pause,
    Quit,
}

pub(crate) struct DesktopTray {
    _events: Task<()>,
    icon: TrayIcon,
    items: [MenuItem; 4],
    presentation: Presentation,
}
impl Global for DesktopTray {}

#[derive(PartialEq, Eq)]
struct Presentation {
    labels: [String; 4],
    enabled: [bool; 4],
    tooltip: String,
}

impl Presentation {
    fn new(controller: &Controller) -> Self {
        let strings = &controller.strings;
        let usable = controller.connected && !controller.quitting;
        let can_apply = |action: TaskAction| {
            usable
                && controller
                    .list
                    .rows
                    .values()
                    .any(|row| action.accepts(row.task.state) && !controller.busy(row.task.id))
        };
        let tooltip = if controller.connected {
            let mut args = fluent_bundle::FluentArgs::new();
            args.set("active", controller.list.active().to_string());
            args.set(
                "speed",
                strings.bytes(controller.list.total_speed(controller.now())),
            );
            strings.format("desktop-tray-status", Some(&args))
        } else {
            strings.text("desktop-tray-disconnected")
        };
        Self {
            labels: [
                "desktop-tray-show",
                "action-start-all",
                "action-pause-all",
                "desktop-tray-quit",
            ]
            .map(|key| strings.text(key)),
            enabled: [
                !controller.quitting,
                can_apply(TaskAction::Start),
                can_apply(TaskAction::Pause),
                !controller.quitting,
            ],
            tooltip,
        }
    }
}

pub(crate) fn init(cx: &mut App) -> anyhow::Result<()> {
    let controller = cx.global::<DesktopState>().controller.clone();
    let presentation = Presentation::new(controller.read(cx));
    let show = MenuItem::with_id(
        "od-show",
        &presentation.labels[0],
        presentation.enabled[0],
        None,
    );
    let start = MenuItem::with_id(
        "od-start",
        &presentation.labels[1],
        presentation.enabled[1],
        None,
    );
    let pause = MenuItem::with_id(
        "od-pause",
        &presentation.labels[2],
        presentation.enabled[2],
        None,
    );
    let quit = MenuItem::with_id(
        "od-quit",
        &presentation.labels[3],
        presentation.enabled[3],
        None,
    );
    let menu = Menu::new();
    menu.append_items(&[&show, &start, &pause, &quit])?;
    let builder = TrayIconBuilder::new()
        .with_id("com.oddlydownloader.desktop")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(&presentation.tooltip);
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(crate::tray::probe_icon()?);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(crate::tray::probe_icon()?);
    let id = builder.id().clone();
    let (sender, receiver) = async_channel::bounded(32);
    let clicked = sender.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if event.id() == &id
            && matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            )
        {
            let _ = clicked.try_send(Action::Show);
        }
    }));
    let ids = [
        show.id().clone(),
        start.id().clone(),
        pause.id().clone(),
        quit.id().clone(),
    ];
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if let Some(index) = ids.iter().position(|id| id == &event.id) {
            let _ =
                sender.try_send([Action::Show, Action::Start, Action::Pause, Action::Quit][index]);
        }
    }));
    let icon = builder.build()?;
    let events = cx.spawn(async move |cx| {
        while let Ok(action) = receiver.recv().await {
            cx.update(|cx| match action {
                Action::Show => show_window(cx),
                Action::Start => controller.update(cx, |controller, cx| {
                    controller.bulk(TaskAction::Start, true, cx)
                }),
                Action::Pause => controller.update(cx, |controller, cx| {
                    controller.bulk(TaskAction::Pause, true, cx)
                }),
                Action::Quit => controller.update(cx, |controller, cx| controller.quit(cx)),
            });
        }
    });
    cx.set_global(DesktopTray {
        _events: events,
        icon,
        items: [show, start, pause, quit],
        presentation,
    });
    cx.on_app_quit(|cx| {
        if cx.has_global::<DesktopTray>() {
            drop(cx.remove_global::<DesktopTray>());
        }
        async {}
    })
    .detach();
    Ok(())
}

pub(crate) fn update_status(controller: &Controller, cx: &mut App) -> anyhow::Result<()> {
    if !cx.has_global::<DesktopTray>() {
        return Ok(());
    }
    let next = Presentation::new(controller);
    let tray = cx.global_mut::<DesktopTray>();
    for (index, item) in tray.items.iter().enumerate() {
        if next.labels[index] != tray.presentation.labels[index] {
            item.set_text(&next.labels[index]);
        }
        if next.enabled[index] != tray.presentation.enabled[index] {
            item.set_enabled(next.enabled[index]);
        }
    }
    if next.tooltip != tray.presentation.tooltip {
        tray.icon.set_tooltip(Some(&next.tooltip))?;
    }
    tray.presentation = next;
    Ok(())
}
