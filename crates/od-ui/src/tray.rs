//! The native callbacks only enqueue commands; GPUI owns all window mutations.

use std::rc::Rc;

use gpui_kit::{App, Global, Task};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};

use crate::{localization::Localizer, probe::show_probe_window};

#[derive(Clone, Copy)]
enum Command {
    Show,
    Quit,
}

pub(crate) struct TrayProbe {
    // Cancel the foreground task before releasing the native icon on this thread.
    _events: Task<()>,
    _icon: TrayIcon,
}

impl Global for TrayProbe {}

pub(crate) fn init(strings: Rc<Localizer>, cx: &mut App) -> anyhow::Result<()> {
    let show = MenuItem::with_id("od-p0-show", strings.text("tray-show-window"), true, None);
    let quit = MenuItem::with_id("od-p0-quit", strings.text("tray-quit"), true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &quit])?;
    let builder = TrayIconBuilder::new()
        .with_id("com.oddlydownloader.p0-tray")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(strings.text("tray-tooltip"));
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(probe_icon()?);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(probe_icon()?);
    let (sender, receiver) = async_channel::bounded(32);
    let icon_sender = sender.clone();
    let icon_id = builder.id().clone();
    // Install handlers before creating a native icon that can already emit events.
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if event.id() == &icon_id
            && matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            )
        {
            let _ = icon_sender.try_send(Command::Show);
        }
    }));
    let show_id = show.id().clone();
    let quit_id = quit.id().clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let command = if event.id == show_id {
            Command::Show
        } else if event.id == quit_id {
            Command::Quit
        } else {
            return;
        };
        let _ = sender.try_send(command);
    }));
    let icon = builder.build()?;

    let events = cx.spawn(async move |cx| {
        while let Ok(command) = receiver.recv().await {
            cx.update(|cx| match command {
                Command::Show => show_probe_window(strings.clone(), true, cx),
                Command::Quit => cx.quit(),
            });
        }
    });
    cx.set_global(TrayProbe {
        _events: events,
        _icon: icon,
    });
    cx.on_app_quit(|cx| {
        if cx.has_global::<TrayProbe>() {
            drop(cx.remove_global::<TrayProbe>());
        }
        async {}
    })
    .detach();
    Ok(())
}

pub(crate) fn probe_icon() -> Result<Icon, tray_icon::BadIcon> {
    // Original, synthetic download glyph; the product icon is a P2 decision.
    let mut rgba = vec![0; 24 * 24 * 4];
    for y in 0_usize..24 {
        for x in 0_usize..24 {
            let shaft = (10..14).contains(&x) && (3..14).contains(&y);
            let head = (11..19).contains(&y) && x.abs_diff(11) <= 18 - y;
            let base = (4..20).contains(&x) && (21..23).contains(&y);
            let sides = ((4..6).contains(&x) || (18..20).contains(&x)) && (18..23).contains(&y);
            if shaft || head || base || sides {
                let offset = (y * 24 + x) * 4;
                rgba[offset..offset + 4].copy_from_slice(&[54, 115, 225, 255]);
            }
        }
    }
    Icon::from_rgba(rgba, 24, 24)
}
